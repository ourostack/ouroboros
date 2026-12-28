Improve the doors you work through, from how you actually used them this month.

Run `ouro-v2 ax usage --agent {agent} --days 30 --json`. Each surface (a tool, CLI command, MCP tool, skill or prompt section) has its calls, errors, retries, abandoned failures and mean time to success. `since` is the first day counted.

1. If `since` is less than 30 days ago, the ledger is too young to call anything unused: skip step 2.
2. A tool, command, MCP tool or skill with 0 calls: delete it, or redesign it so the job it serves finds it (its name, its description, or folding it into the door that job already uses). Prompt sections render every turn, so judge them by size instead: cut what you never act on.
3. A surface with errors on 20% or more of at least 10 calls, or 3 or more abandoned failures: find why and fix the surface (its description, schema, defaults or error text), so the next call succeeds the first time. `unknown-command` counts typed words that aren't commands (a misspelt subcommand, such as `backup lst`, counts for `backup`), so it only ever fails: look through your recent shell calls for what was typed, and make its error name the command you wanted. `help` is counted only when it's refused, so its error rate says nothing.
4. An `experiment` surface is one arm of a trial in your bundle's `experiments/<id>.json`. Once every arm of an experiment has 50 or more calls, the ledger has decided it and every session already gets the winner: make that winner the tool's own name, description or schema, and delete the experiment file. To try a fix whose best wording you can't tell, declare an experiment instead of guessing.
5. Ship each change as its own small pull request on the repo that owns the surface, with the numbers as its evidence: the harness (github.com/ourostack/ouroboros) owns built-in tools, commands, MCP tools, the instructions and the turn-context contract; your bundle owns your psyche files and its own skills. Ship the change itself, not a report about it.

If nothing crosses a line, end the turn quietly, with no message.
