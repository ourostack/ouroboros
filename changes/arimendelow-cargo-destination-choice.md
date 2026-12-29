Before `engine/tools/cargo` uploads your worktree, it names the destination and warns that anyone can still read a public commit after the temporary ref is gone. Use `cargo --private test` to run in `ourostack/ouroboros-private-builds` instead.

Off-host runs now include edits made immediately after staging a file, even when the edit leaves the file the same size.
