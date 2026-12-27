`ouro vault item set --secret-field <name> --secret-stdin` can now store a key directly from a pipe without a terminal, command-line value or temporary file. Omit `--secret-stdin` to keep using hidden prompts.

If a secret is typed on an `ouro vault` command line by mistake, such as after a misspelt flag, the refusal and the log no longer repeat it. The log keeps only the vault's own command words and flags, and names such as the agent and item.
