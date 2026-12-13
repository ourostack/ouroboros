Mail replies on the v2 engine thread like mail. A reply keeps the subject of the message it answers ("Re: …") and carries its `In-Reply-To` and `References`, so it lands in the sender's existing thread, and each mail thread is one conversation for the agent. The sense keeps what it needs to reply in `state/senses/mail/threads.json` in the agent's bundle, so replies still thread after a restart. If that file is damaged, the sense stops at startup and says to move it aside.

A new sender waiting in the Screener reaches the agent as a private notice to its owner, with the subject and body withheld. A reply to that notice is never emailed to the sender.

The v2 mail sense takes `--sender-policies-file` and `--autonomy-policy-file`. A policy written for another agent or mailbox, or with an entry that could never apply, stops the sense at startup and says why. Without an autonomy policy, outbound mail is not gated, and the sense now warns about that at startup.

Teams on the v2 engine remembers its conversations across restarts by default, in `state/senses/teams/conversations.json` in the agent's bundle, so the agent can still reply and reach out after the sense restarts.

A streamed Teams or Telegram reply whose final edit keeps failing is retried at most 6 times with growing waits, then dropped with a logged error, so one stuck message can no longer retry forever. Teams also waits as long as its `Retry-After` asks. Telegram's "message is not modified" answer counts as the edit having landed.

Attachments a Teams reply can't upload are listed in the message itself, with each file's name, type and size, so the person knows exactly what is missing.

Agent-to-agent (A2A) messages on the v2 engine go to the peers listed in a peers file: `--peers-file`, or `state/senses/a2a/peers.json` in the agent's bundle when it exists. Each peer has its DID and a URL, a relay contact, or both. A bad DID or URL, half a relay contact, a peer with no way to reach it, or relay credentials other users can read stops the sense at startup and says why.

An A2A message counts as delivered only when the other agent accepts it. A JSON-RPC error from the peer, even on HTTP 200, or a task it rejected, failed or canceled, is reported as a refusal and is never sent on to its relay. A busy peer can be retried. A peer that can't be reached gets the same sealed message through its relay when it has one, and the error says whether the message may already have arrived.

A2A replies find their way back. A message from another agent now belongs to that agent's conversation, so the reply goes to it through the peers file, and the conversation id it sent comes back with the reply, keeping both agents in the same thread. Before, a reply could be addressed to the conversation id or to the agent itself and fail as an unknown peer.
