Agents that are A2A peers now read each other's doctor, so one that still answers but is half alive (a sense down, a credential gone) is noticed by an agent on another machine. Every 30 minutes the daemon runs each peer's own `ouro-v2 doctor` over ssh, by the agent and machine the peer's card names. A line that turned red wakes the agent once, with its fix. Failed turns, and red lines whose fix is a person's choice, don't. There is nothing to set up beyond ssh between the machines, and without it the peer is simply not read. The `peers` line of `ouro-v2 doctor` says how long ago each peer's doctor was read, or why it wasn't.

`ouro-v2 doctor` run over ssh no longer calls a lane red because the ssh session can't open the login keychain, when the running daemon holds the credential.

A failed turn turns doctor's `work` line red for 3 hours, not 24. Older failures from the last 24 hours are still mentioned on the green line.
