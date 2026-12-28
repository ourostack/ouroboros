You can try ouro-v2 with no account and no API key: with no agent yet, `ouro-v2 up --synthetic` makes one called `tryout` and starts it. It has no AI behind it and repeats back what you write. Once you make your own agent, `ouro-v2` commands that name no agent are about that one; `tryout` keeps running until you stop it with `ouro-v2 down --agent tryout`.

- `ouro-v2 status` says an agent is stopped, and how to start it, instead of "ready" when its daemon isn't running. Straight after `ouro-v2 down` it no longer fails with "database is locked".
- `ouro-v2 <command> --help` shows what that command does and takes instead of the list of every command.
- `ouro-v2 doctor` lists what stops an agent before the reminder that it has only one copy.
