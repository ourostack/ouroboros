`ouro-v2 restart --agent <agent>` restarts an agent's daemon and its senses under launchd, on the binaries and settings now on disk. An agent can run it from its own shell: the daemon hands the restart to a separate launchd job, so the command isn't killed by the restart it asked for. Running turns get up to 10 minutes to finish. Nothing is stopped if the installed `ouro-v2` would not start again. Doctor's advice now names this command.

When `ouro-v2 doctor --fix` restarts a sense, it now reloads the sense's LaunchAgent. It used `launchctl kickstart`, which can leave a job refusing to start once its program has been replaced.

When a cancel also drops messages queued behind the turn it stops, the agent is told about each one and where to read it.
