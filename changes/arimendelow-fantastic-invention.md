An agent's Friends MCP server now updates by itself when a new release is published, unless the agent's `autoUpdate` is off. Ouro tries the new release while the agent is idle and keeps the working one if it fails. `ouro-v2 doctor` shows which release is running, which is published, and why an update was held or failed.

To keep a Friends server on its exact version, run `ouro-v2 mcp updates friends --mode pinned --agent me`; `--mode auto` follows releases again.
