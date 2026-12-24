An `ouro-v2` agent set up on a second machine from a copy of the first one's database no longer restarts the first machine's background jobs and monitors, or reruns the turns and answers it was in the middle of. Each job and turn now records the machine it runs on.

Older `ouro-v2` builds can still open the agent's database afterwards, so an update that fails can go back.

When an agent moves to a new machine this way, a message the old machine was in the middle of answering gets its answer from the new one, about 3 minutes after that chat's sense went off on the old machine.
