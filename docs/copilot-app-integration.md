# Ouroboros in the GitHub Copilot app and in ACP clients

The GitHub Copilot app talks to Ouroboros directly: `sense-ahp` is a local Agent Host Protocol (AHP) 1.0 server that the app connects to, and every prompt goes straight to the Ouroboros daemon. Editors and agent panes that speak the Agent Client Protocol (ACP) run `ouro-v2 acp-serve` over stdio instead. Neither path needs a relay session.

How this fits the rest of the engine is in the [v2 architecture](architecture/rust-v2-architecture.md); moving a v1 agent onto v2 is in the [cutover runbook](migrations/v1-to-v2-cutover.md).

```mermaid
flowchart LR
    app["Copilot app<br/>(AHP client)"] -- "AHP 1.0 over ws://127.0.0.1:port" --> ahp["sense-ahp"]
    ahp -- "Sense Protocol over the bundle's sense socket" --> daemon["ouro-v2 daemon<br/>(sense host, turns, model, tools)"]
    editor["Editor or agent pane<br/>(ACP client)"] -- "ACP over stdio" --> acp["ouro-v2 acp-serve<br/>(runs turns in its own process)"]
```

## Set up the Copilot app connection

1. Turn the sense on in the bundle's `agent.json`, and name the address it will listen on so `ouro-v2 doctor` can check it:

   ```json
   "senses": { "ahp": { "enabled": true, "listen": "127.0.0.1:<port>" } }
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
| `--state-file <path>` | Keeps sessions, chats, finished turns and waiting messages across restarts. Without it, nothing is saved. |
| `--staging-dir <path>` | Where files attached to prompts are staged for the daemon, which accepts them only under `<bundle>/state/senses/`. Without it: `<bundle>/state/senses/ahp-staging` for a state file in `<bundle>/state/senses/ahp/`, else `ahp-staging` beside the state file. |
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

`ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro` prints an `ahp` line: red, with the fix, when the daemon is not running, the sense is not connected to it, or the sense reports a problem (such as refused frames) with its heartbeat. It needs no address in `agent.json`.

## What you see in the app

**Replies stream.** Ouroboros's reply appears as it is written. When the turn ends, the app gets only text it has not been shown yet. If the final reply differs from what streamed, it arrives as a new part whose action carries `_meta["ouro.replaces"]` with the id of the part it supersedes.

**Approvals are tool calls.** When Ouroboros needs approval before acting, the app shows a tool call waiting for confirmation, with the card's title, details and its Approve and Deny options. The choice goes back to the daemon with the digest the daemon issued for that approval, so an answer can only approve the exact action it was shown. An answer whose approve-or-deny flag disagrees with the option picked, or that names an option the card does not have, is refused. The card stays open until the daemon takes the answer. While the daemon is away the answer is kept and sent when it is back, the turn says that it waits, and stopping the turn takes it back. If the daemon refuses it, the turn says why and the card can be answered again. The answered card ends its turn, and Ouroboros's continued reply arrives as a turn of its own. A card still waiting when the app disconnects stays open, so the app can answer it after it reconnects.

**Stop works mid-turn.** Stopping a turn tells the daemon at once, and the daemon stops the model and its tools. A new prompt sent right after a stop reaches the daemon after the stop, and any late text from the stopped turn is dropped.

**Messages queue, and steering changes the running turn.** A message sent while a turn runs waits in the queue, which the app can reorder; queued messages start in the order shown. A steering message skips that queue: plain text from the person the turn is answering reaches the running turn before its next model step, and anything else (an attachment, another client, a turn already ending) runs as the next turn. It stays the chat's pending steering message until the daemon takes it. If the daemon cannot take it in time, the running turn shows a notice naming it, and it runs as the next turn; sending it again tries at once, and a refusal for good removes it and says why. A steering message sent while the chat is idle starts a turn.

**Attached files reach Ouroboros.** Files attached inline to a prompt are staged (see `--staging-dir`) and reach the model, up to 10 files of 25 MiB each, and a prompt can be a picture alone. A file's type comes from its bytes where they show it, and a type the daemon does not accept is refused. Attachments sent as links are not fetched; the model reads a line naming each attachment it did not get.

**History survives restarts.** With `--state-file`, the session and chat links the app holds keep working after a restart, and each chat keeps reaching the same Ouroboros conversation. Queued and steering messages the daemon had not taken yet are sent after the restart, in order, each once. One the daemon cannot take within 15 seconds of its turn shows as failed, and is not sent later. A chat shows its latest 50 turns, and the app pages in older ones (`fetchTurns`).

**A slow app never holds anything up.** Each connection has its own outgoing queue. Streamed text still waiting to be sent merges into one message, so a slow app gets fewer, larger updates. An app that falls more than 4,096 messages or 32 MiB behind is disconnected, and it catches up from a fresh snapshot when it reconnects. Its stop requests, the daemon and other apps are never kept waiting.

## Use Ouroboros from an ACP client

Point the client at this command:

```bash
ouro acp-serve --agent <agent>
```

The client's prompts run at trust level `own` on the `outward` provider lane. To choose others, point the client at `ouro-v2 acp-serve --bundle ~/AgentBundles/<agent>.ouro` with `--trust` and `--lane`.

- **Below `--trust family`, the agent edits files but doesn't commit.** Its file tools edit the folder, except a repository's own files: everything in `.git`, and any folder with Git's `HEAD` file. Its shell commands read the folder and write only to `$TMPDIR`; it can build or test a copy there, with the system's own tools and no network. On a Mac those are Apple's Command Line Tools, chosen with `export DEVELOPER_DIR=/Library/Developer/CommandLineTools`: the ones inside the Xcode app don't start there. MCP servers the client declares run with whatever access the client gives them. A session opened on the agent's bundle itself follows the same rules as its chats instead. With `--trust family`, its shell commands run outside the sandbox, with your files, your network and your keychain, as your own terminal's do.
- **Each session works in the folder its client opened.** `session/new` resolves `cwd` to the real folder it names, and the session's file and shell tools work there, not in the agent's bundle unless it is that folder. It refuses a `cwd` that is missing or not a folder, the root of the filesystem, or inside the bundle's `state/` folder, and its reply's `_meta.ouro` names the folder and the MCP servers the session took.
- **The client's MCP servers join the session.** Each server the client declares in `mcpServers` starts in the session's folder, and its tools join as `mcp__<name>__<tool>`; its destructive tools ask the client first. A server whose name one of the agent's own MCP servers already uses, or whose `env` or `headers` name the agent's vault, is refused. Sessions share only the bundle: each has its own tools, MCP servers and conversation, and their turns can run at once.
- **Replies stream** as `agent_message_chunk` updates, and the end of the turn adds only text not yet sent.
- **`session/cancel` stops the turn's model and tools**, and the prompt answers `cancelled`. No more text is sent after the cancel.
- **Approvals show the tool call first.** The client gets a `tool_call` with the tool's name and input, then a permission request for it. Allowing it moves the call to `in_progress`, then `completed`; rejecting it marks it `failed` with "Not approved", and the tool does not run. If the client cancels instead of answering, the tool does not run, and the session's next prompt declines the approval before the turn starts, so the conversation carries on.
- **Each ACP session is its own conversation**, kept by the daemon as session `acp:<sessionId>`.
- **A closed chat can be opened again.** `session/load` opens a saved ACP chat by its `sessionId`, in the folder and with the MCP servers the client names, checked as in `session/new`. The client first gets what was said, as `user_message_chunk` and `agent_message_chunk` updates, without tool calls. An approval the chat was still waiting for is declined at the next prompt. An id with no saved chat gets `-32002`. A chat held at a higher trust than the server's `--trust` is refused, and the error names the trust to start with. So is the next prompt in a chat that a server of higher trust has gone on with since.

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

- **ACP tool progress covers approval-gated tools only.** The daemon does not yet report each tool call to `acp-serve` while a turn runs.
- **`acp-serve` runs turns in its own process** against the bundle. It does not attach to a running daemon, so the daemon's status does not show its turns.
- **Loopback `ws://` only.** `wss://` is not implemented, and non-loopback addresses are refused.
- **No replay log.** A reconnecting app gets fresh snapshots of the sessions and chats it was subscribed to instead of the actions it missed.
- **A stop can race a reply.** A reply the daemon began before the stop reached it can still arrive, as a separate turn.
- **A sense restart ends the running turn.** It is saved as cancelled (a crash loses it), and an approval answer the daemon had not taken yet is not kept. Without `--state-file`, queued and steering messages are lost too.
- **Staged files stay.** Files staged for attachments are not cleaned up; a file sent again reuses its staged copy.
