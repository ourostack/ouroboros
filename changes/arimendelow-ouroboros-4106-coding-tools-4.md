An agent can hand a long job to a coding tool. Name the tool under `codingTools` in `agent.json`, as four shell commands that start it, read its status, tell it something and stop it. `hand_off` then takes the tool's name and a folder, and the agent is woken when the tool finishes, asks something or goes quiet.

A coding tool's command that prints more than the capture limit now reports that its reply was cut off rather than accepting a partial handle or result.
