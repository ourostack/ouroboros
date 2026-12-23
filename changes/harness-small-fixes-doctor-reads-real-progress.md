`ouro-v2 doctor` no longer calls a long turn stuck, and tells you to restart, while the turn is still working. It now asks the running daemon how each turn is moving.

`ouro-v2 doctor --probe` waits out a short rate limit, as a real turn does, instead of calling the model broken. A model that stays limited is still red, once however many lanes use it, and the advice is to look at what else is using the account, not at the credential.
