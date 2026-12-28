A product built on the harness can now name the saved keys and passwords that must never reach a conversation (`tools.hiddenValues`). When a command prints one, or the agent reads or searches a file that holds it, the agent sees `[hidden: <name>; read it into a variable]` in its place, and so does the copy saved of a long output. The command itself still gets the real one.

A line that a background command prints in two pieces now shows as one line in `shell_status` and `shell_tail`.
