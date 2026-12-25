For an agent on ouro-v2, `ouro a2a card` shows the card the agent really serves, with its DID and who can open it. It used to make one up, with an address that didn't work. `ouro a2a identity --agent <name>` prints the agent's DID.

`ouro a2a escalation`, `delegated-commands` and `serve` no longer pretend to work for an agent on ouro-v2: they say what it has instead and which command to run. `ouro a2a --help` lists every subcommand.
