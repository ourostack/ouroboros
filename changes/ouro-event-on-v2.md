`ouro event submit` now reaches an agent that runs on ouro-v2: the event goes into the log its watches read, the answer says whether it was added and when it wakes the agent, and the same event sent twice is added once. `--agent` can be left out when there is one agent.
- `ouro event submit --priority high` works as documented; it was refused as an extra word.
- `ouro event` and `ouro friend` without a subcommand now list their own commands instead of every `ouro` command.
