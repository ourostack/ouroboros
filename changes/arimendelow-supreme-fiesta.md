`ouro vault item status` now shows how to pipe a value saved with `ouro vault item set` into another command. `ouro vault item get` passes one secret field without adding a newline and refuses to display it at a terminal.

An agent's shell, in v1 and v2, now runs `ouro vault item get` only for the agent's own vault, in a family chat, and only as one pipe into a command that uses the value. Anything that would show the value in the chat, such as `| cat`, is refused with the form that works. Searching for the words or naming them in a commit message still runs.
