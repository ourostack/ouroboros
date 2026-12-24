`ouro mcp list`, `ouro mcp call` and every `ouro desk` command now work for an agent on ouro-v2: they start its MCP servers themselves, so no daemon has to be running, and with one such agent on the machine they need no `--agent`. A tool that asks for a person's approval is refused with where to approve it.

`ouro desk task show <track>/<slug>` shows the task. It searched for the task's folder name, which finds nothing unless the card's text has it.
