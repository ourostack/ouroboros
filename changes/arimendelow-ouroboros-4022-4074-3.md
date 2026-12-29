On Ouro v2, the now board shows each part of an ask with the state and evidence of its card row, and says which rows are ready to check. `track_promise` gives the agent the Desk updates that mark the rows a person asked for. Delivery alone never ticks a step.

On Ouro v2, a part of an ask no longer looks covered once what it waited for has happened. A card row can say `waits for owner/repo#12`, `waits for owner/repo#12 to be released in v2-*` or `waits for 2027-01-04` in its Evidence, and the now board says when that has happened, even if a watch or a task is still set.
