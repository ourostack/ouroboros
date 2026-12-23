`ouro` commands that need an agent now find every agent on ouro-v2. Before, an agent with no vault, sync or v1 sense was left out, so with only that agent on the machine, commands such as `ouro friend list` said there was no agent.

When there are several agents and no terminal to ask in, `ouro` now lists their names and exits 1 straight away. Before, it asked anyway: a script could wait forever, or go on as if the command had worked.
