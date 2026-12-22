The v2 daemon gives each MCP server 15 seconds to start. Other turns can use connected servers while one starts. The daemon log names each server as it starts. The log and status report startup failures and timeouts without copying server replies or startup stderr, which can contain secrets.

`list_scheduled_tasks` shows a monitor that is still watching after an interrupted wake, even when you ask for active tasks only.
