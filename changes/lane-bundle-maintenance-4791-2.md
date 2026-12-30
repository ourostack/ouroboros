Bundle sync saves both copies' work to the remote before it tidies the repository. Tidying has a limit of its own, so on a slow machine a long repack no longer uses up the fetch's time and fails the sync before it pushes. The next sync waits for it, `ouro-v2 doctor` and the agent's own status say when it is running, and stopping the daemon ends it; a later sync does it again. Hung fetches and pushes still time out.

When the daemon stops, it first asks the commands still running to end and gives them up to a second to clean up, so git takes its locks away. It used to kill them at once.
