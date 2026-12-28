`ouro-v2 status --json` keeps the sense socket reported by `up` even if the running daemon misses the first status request. It still reports `not_answering` until the daemon responds.
