A restart no longer gives up on a daemon that loads and then crashes. `ouro-v2 restart` keeps its launchd job until a daemon answers, and `ouro-v2 doctor` is red with the reason until then.

An agent's A2A peers now notice when its daemon is dead and its senses still run. The agent card says whether the daemon answers, and a peer counts "no" as a missed check. Before, the card kept answering and the peer saw nothing wrong. Both agents need this version.

`ouro-v2 restart` looks in the process list for daemons running on the agent's bundle and stops the ones launchd doesn't run, by force if one hangs. It used to know only the one named in `state/daemon.json`, so another could survive the restart.
