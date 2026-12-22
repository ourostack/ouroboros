A limit in `agent.json` now needs an entry under `origins` saying who chose it, when, why and how sure they were. Doctor names each one without it as an unowned limit, and bundle sync leaves `agent.json` out while it has a new one.

A new agent's `agent.json` no longer sets `contextMargin`, which only repeated the default.
