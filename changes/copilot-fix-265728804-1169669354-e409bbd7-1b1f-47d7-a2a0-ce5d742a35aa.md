Each Family and Own shell session now has its own short, persistent temp folder, including background jobs and work resumed after a daemon restart. Guest chats keep their existing paths. Use `$TMPDIR` on Unix or `%TMPDIR%` in Windows cmd for session scratch: host `/tmp` is shared, and container `/tmp` is temporary.

The agent is told to leave pre-existing folders and their contents alone, even when `mkdir -p` succeeds, and to put new scratch in its session's temp folder rather than an obvious name in shared state. Existing shared scratch is left in place; there is no automatic cleanup.
