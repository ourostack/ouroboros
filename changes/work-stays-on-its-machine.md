An `ouro-v2` agent that runs on several machines now does each scheduled task on the machine it was made on, and each habit on the machine its file names with `machine:`. Another machine takes the work over once that one has been quiet for 3 minutes. `list_scheduled_tasks` shows the machine, and `tune_habit` sets it for a habit.

A second machine can be set up from a copy of the first one's database without taking the first one's tasks for its own. Update the first machine and start it once before you copy.

Switching a task off on one machine no longer switches it off on the others. Cancelling it still ends it everywhere.
