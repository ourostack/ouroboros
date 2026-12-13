Streamed reply parts from the AHP sense now carry the `kind` field AHP 1.0 uses to tell parts apart. They carried `type`, which AHP 1.0's reference types read as an unknown part that client reducers ignore, along with the text streamed into it. Chats saved by earlier versions are fixed as they load.

Approvals reach AHP clients such as the GitHub Copilot app as tool calls waiting for confirmation, with the card's Approve and Deny options. The answer goes back with the digest issued for that approval, and a card still waiting when the app disconnects can be answered after it reconnects.

The AHP sense never waits on a slow app. Each connection has a bounded outgoing queue that merges streamed text, and an app that falls too far behind is disconnected and catches up from a fresh snapshot, so stop requests, the daemon and other apps keep moving.

`GET /health` on the AHP sense's port reports whether it is linked to the daemon, how many apps are connected, chats with a turn running, when a turn last ended and how many client messages it refused. It answers 503 when there is a problem and 403 to non-loopback callers.

The AHP sense now accepts a new order for queued messages (`chat/queuedMessagesReordered`). After a restart, a chat shows its latest 50 turns and pages in older ones on request (`fetchTurns`).

`ouro-v2 acp-serve` streams replies as they are written, `session/cancel` stops the running turn, and a tool call that needs approval appears as an ACP tool call before the permission request. A session whose client cancelled while asked for approval keeps working: its next prompt declines that approval first, so the model never sees a tool call without a result. Turns the daemon kept in its history no longer end with `refusal`, which ACP defines as a prompt left out of the conversation from then on.

New guide: `docs/copilot-app-integration.md` covers setup, health checks and limits for the Copilot app and ACP clients.
