`ouro-v2 clone <remote>` brings an agent to a new computer in one command: it fetches the agent from its git remote, turns its sync on, checks that its vault opens, starts it, and lists what it could do on its other computers and can't do here. If something stops it, such as a locked vault, run the same command again and it goes on from there.

`ouro clone` now does this for an agent on ouro-v2, and has you unlock its vault on the way, instead of printing the steps to take.
