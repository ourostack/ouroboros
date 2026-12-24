A turn is no longer lost when a rate-limited model is slow to say so. The v2 daemon used to count the time a refusal took to arrive against the two minutes it allows for retrying, so one refusal that took 126 s ended the turn without a single retry. Now only the waits between tries count: the daemon waits and tries again however long the refusals took.

Waits between tries now last as long as they should on a busy machine, where a 1 s wait could take 4 s.

A model provider that goes silent is now given up on after two minutes on every request. Before, a request that reused an open connection had no limit and could wait for ever.

When a turn fails and the client that asked for it has already gone, the agent is told at once instead of at the daemon's next start, so it can answer what still matters.

The daemon's log now says how long each model took to refuse (`took_ms` on `provider_failover` and `provider_failover_exhausted`).
