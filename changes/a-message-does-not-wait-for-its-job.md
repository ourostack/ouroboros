Sending an agent a message with `ouro msg` no longer keeps two extra Node processes in memory until the agent has finished: the command leaves as soon as the message is accepted, and the `ouro` launcher becomes the command instead of waiting beside it. A version installed by the unattended updater now puts its own launcher in place when its daemon starts, so machines that only update by themselves get this too.

The check of each agent's MCP bridge, which starts a whole Ouro process, now runs once an hour while the bridge answers, and at once when one of the agent's senses changes state. A failing check is repeated after 2 minutes, then less often, up to every 10.

Because the launcher no longer stands between them, `ouro mcp-serve` now sees the program that started it. A Claude Code session keeps its conversation with the agent when it reconnects.
