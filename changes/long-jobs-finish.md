A long job no longer stops after 24 steps or 24 tool calls. A turn runs for as long as it keeps getting somewhere, so nobody has to say "continue". One that repeats itself is still stopped, and so is one whose last 50 lookups only gave results it already had.

`report_failure` and messages to people are never refused because of how many calls came before. A turn stopped for getting nowhere can still send one, so the agent isn't left saying that a report went when it didn't.

The settings `context.maxStepsPerTurn` and `context.maxAutoContinuations` are gone. An `agent.json` that still has them loads as before, and they do nothing.
