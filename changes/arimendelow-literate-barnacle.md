`ouro-v2 peer-board` now reads the board without starting job recovery, so it no longer waits for a process check on every background job.

When the daemon restarts it checks each local running job once instead of twice, still recovering saved exit codes and recognizing reused process IDs.
