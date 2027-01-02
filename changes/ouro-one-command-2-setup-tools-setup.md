`ouro-v2 setup --tool claude-code` and `--tool codex` connect a coding tool to an agent without the Node program. Everything already in your settings stays: a server that already reaches the agent is left alone, and one whose program is gone is mended with its other settings kept.

Hooks that `ouro setup` added to Claude Code while an agent was on v1 keep working: `ouro-v2 hook` answers them at once and never fails.
