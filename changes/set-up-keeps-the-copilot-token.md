When an agent sets up a new agent on somebody's GitHub Copilot account on a shared computer, the `set-up-an-agent` skill now has it sign that account out of `gh` afterwards, with `--no-revoke`. Since `gh` 2.106.0 a plain `gh auth logout` cancels the token the new agent uses, so the new agent would have stopped answering.

If somebody says the Telegram they are writing from isn't theirs, the agent setting theirs up now has them write to the new bot from their own account and goes by that. Before, it could hold back or switch off a working agent over it.
