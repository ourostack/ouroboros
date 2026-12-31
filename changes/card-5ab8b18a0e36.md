A message to another agent that says it's busy is no longer dropped. `send_message` answers that they're busy and when it will stop trying, and the daemon keeps sending the message under the same key, across restarts, until it's taken, also when they restart or can't be reached in between. If it never gets there, the agent is woken with the text, and told whether it may have arrived, so it can decide what to do. The daemon still never retries a message that timed out, since it may have arrived.

`ouro-v2 doctor` names the agent that is busy, instead of saying our own a2a sense needs fixing.

When an agent sends another agent a progress note, questions that arrive after it still get their own answer.
