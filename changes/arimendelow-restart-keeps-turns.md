A v2 daemon that restarts no longer loses the turns it was running. The next daemon goes on with each one from its last finished step, and the reply lands in the same conversation. Chat, MCP, habit and scheduled-task turns are all covered. A turn you stop yourself by ending its `ouro-v2` command stays stopped. A tool call that had finished isn't run again, and a message that had gone out isn't sent again. If a call was still running when the daemon stopped, the agent is told its outcome is unknown and checks before repeating it. `ouro-v2 doctor` no longer counts such a turn as failed, unless restarts cut it off 3 times.

A one-shot reminder that a restart cut off now runs again as the same reminder. It used to be marked interrupted and never ran.

A turn an older version was running when you update can't be picked up, because that version saved too little of it. Doctor reports it once.
