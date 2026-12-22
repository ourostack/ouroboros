In the v2 engine, the shell in a Family-trust turn (you and your family) now runs unsandboxed, like your own terminal: every file, `/tmp`, the keychain and the network. Turns below Family stay in the OS sandbox. `read_file`, `write_file`, `edit_file`, `apply_patch`, `grep`, `view_image` and `send_message` attachments follow the same rule, and paths may start with `~/`.

Turns below Family can no longer write what acts for you in the agent's bundle: habits, `hooks.json`, `friends`, `agent.json`, `psyche`, `skills`, `plugins`, `tools`, `senses`, `vault`, `a2a`, `arc`, `.git` and `state` (except `state/tmp`). Before, a friend could write a habit that then ran with your trust. They can still read those files, write everything else, and schedule their own recurring work with `schedule_task`.

There is nothing left to configure, so the `shell` block in `agent.json` (`familyNetwork`, `extraReadRoots`, `extraWriteRoots`, `ownerExecution`) no longer does anything. `ouro-v2 doctor` tells you to remove it.

Each shell result's `sandbox` field says in words which mode ran. When a sandboxed command fails, `if_blocked` says what the sandbox allows, why, and what to do next.
