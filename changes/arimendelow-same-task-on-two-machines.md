An agent that runs on two machines no longer stops syncing because both copies made the same one-time task. The record that got further is kept, so a task that finished or was cancelled on one machine doesn't run again on the other. Two tasks given different words or times still wait for somebody.

Nor does it stop because both machines were active on one day. Each machine now keeps its own file of a day's events, `arc/flight-recorder/events/<day>.<machine>.jsonl`. Older files of a day stay and are still read.
