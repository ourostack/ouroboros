In the v2 engine, the shell in a Family-trust turn (you and your family) now runs unsandboxed, like your own terminal: every file, `/tmp`, the keychain and the network. Turns below Family stay in the OS sandbox. `read_file`, `write_file`, `edit_file`, `apply_patch`, `grep`, `view_image` and `send_message` attachments follow the same rule, and paths may start with `~/`.

There is nothing left to configure, so the `shell` block in `agent.json` (`familyNetwork`, `extraReadRoots`, `extraWriteRoots`, `ownerExecution`) no longer does anything. `ouro-v2 doctor` tells you to remove it.

Each shell result's `sandbox` field says in words which mode ran. When a sandboxed command fails, `if_blocked` says what the sandbox allows, why, and what to do next.
