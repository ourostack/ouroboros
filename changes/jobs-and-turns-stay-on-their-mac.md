An `ouro-v2` agent set up on a second machine from a copy of the first one's database no longer restarts the first machine's background jobs and monitors, or reruns the turns and answers it was in the middle of. Each job and turn now records the machine it runs on.

Older `ouro-v2` builds can still open the agent's database afterwards, so an update that fails can go back.
