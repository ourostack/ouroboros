In v2 the board and `list_scheduled_tasks` show when a watch last checked for exit, output or events. They distinguish quiet watches from frozen or missing jobs, say when the monitor first saw a freeze and make clear when the script's own checks are unknown. A card whose only watch has stopped is idle unless a pending match or the next scan can still wake the agent. Reading a large backlog stays bounded and reports unknown unread output instead of guessing that no match remains.

Process observations finish when their helper exits rather than waiting for unrelated processes that inherited its output.

Read-only watch observations honor native process identity. A container's host client does not prove whether its command is still running, so that observation stays unknown.
