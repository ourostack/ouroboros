Coding tools reach an agent that runs on ouro-v2. `ouro setup --tool claude-code` (or `codex`), `ouro mcp-serve` and `ouro acp-serve` now talk to that agent through ouro-v2, where before they talked to v1's daemon and got no answer. Run `ouro setup` once if the tool isn't connected yet; settings it wrote before start working as they are.

`ouro mcp doctor` and `ouro mcp canary` check an ouro-v2 agent's connection and name the `ouro` commands that fix it. The hooks `ouro setup` adds to Claude Code do nothing for an ouro-v2 agent, so it no longer adds them there.
