A turn that reaches its per-turn step ceiling while making progress now continues automatically in a follow-up turn.

- `runAgent` marks turns that hit `context.maxStepsPerTurn` (default 24) with recent tool progress and wrap up cleanly via `settle` or `rest`. Stagnated, loop-guarded, blocked, errored, suspended, and aborted turns stop without continuing.
- `handleInboundTurn` runs up to `context.maxAutoContinuations` follow-up turns (default 2, configurable in `agent.json`, `0` to disable). Auto-continuation stops when the cap is reached, when the turn is aborted, when a new pending message arrives, or on `voice` turns.
