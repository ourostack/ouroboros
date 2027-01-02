A message to another agent that says it's busy is no longer dropped. `send_message` answers that they're busy and when it will stop trying, and the daemon keeps sending the message under the same key, across restarts, until it's taken, also when a connection to them is refused in between. If it never gets there, the agent is woken with the text, and told whether it may have arrived, so it can decide what to do. The daemon still never retries a message that may have arrived, such as one that timed out or got a proxy's 502 or 503 page instead of their answer.

`ouro-v2 doctor` names the agent that is busy, instead of saying our own a2a sense needs fixing.

When an agent sends another agent a progress note, questions that arrive after it still get their own answer.
