An `ouro-v2` agent set up on a second machine from a copy of the first one's database no longer restarts the first machine's background jobs and monitors, or reruns the turns and answers it was in the middle of. Each job and turn now records the machine it runs on.

This version updates the agent's database, and older `ouro-v2` builds can't open it afterwards. Going back to an older build needs a copy of the database from before the update.
