Promises now keep themselves tidy in the v2 engine ([docs/design/obligations.md](docs/design/obligations.md)).

- `track_promise` is the one way to make a promise. Reflection no longer opens obligations from "I'll ..." lines in the agent's messages; those promises stay in the episode it writes. The reflection result drops `obligations_opened`, `obligations_covered` and `obligations_fulfilled`, and `track_promise` no longer returns `alsoClosed`.
- A promise opened without `due` is due in 14 days. A record with no due date is due 14 days after it last changed.
- A friend's context lists only the promises overdue or due within two days, overdue ones marked, with one line pointing at the rest.
- The daemon's hourly sweep closes a promise still open a week past its due date and writes one line about it in the diary, and deletes promises closed more than 30 days ago.
