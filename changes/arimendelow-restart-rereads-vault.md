Restarting an agent now picks up settings written to its vault since the daemon started. Before, `agent.restart` reused the copy the daemon read at startup, so a setting such as `mailroom.outbound` only took effect after restarting the whole daemon. If the vault can't be read, the agent keeps the settings it had.

One mail message that fails to decrypt no longer breaks `mail_recent`, `mail_search` or `mail_screener`. The list leaves it out and names it, with its reason, under skipped. `mail_body` on that message still shows the error. The advice to rotate keys now appears only when a message's key is missing.

When outbound mail isn't set up, `mail_send` now says which settings to add with `ouro vault config set` and to restart the agent.
