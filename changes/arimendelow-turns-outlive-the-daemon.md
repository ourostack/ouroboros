A daemon that stops now stops the shell commands its turns are running. Before, a command such as a push could keep running while the next daemon went on with the same turn and ran it again.

After a restart, a turn whose old daemon may still be alive is looked at again every minute and goes on once that daemon is gone. Before, it was looked at once and could be lost without a word. Until then its scheduled task or habit waits, so two daemons never work in one conversation.

A scheduled run or habit that fails is now settled as failed. Before, it stayed `pending` for good, and `ouro-v2 doctor` kept counting it. Ones already left that way are settled at the next start.
