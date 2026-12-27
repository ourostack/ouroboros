When a peer explicitly refuses a whole direct A2A message as busy, `send_message` and the Control API report that it is queued, not delivered. The daemon retries with the same key across restarts until the deadline, then notifies the agent privately if delivery failed. A timeout does not authorize another send.

A queued answer or reminder stays with one sender. Retries leave room for fresh messages, and restarting after a tool delivered an answer no longer sends joined messages back for another reply.

Questions that arrive after a progress update still get answered. Replies and approval cards refused as busy wait for a retry slot instead of being treated as lost, and a typed approval still requires the matching card's receipt.

If an older daemon interrupts a queued peer send, its private deadline check can still warn the agent. The check cannot send messages, and a confirmed delivery cancels it.

After a restart, a queued peer message keeps its sending session for the private delivery record. The peer does not receive that session name.
