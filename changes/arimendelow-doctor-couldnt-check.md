`ouro-v2 doctor` says "couldn't check" when GitHub can't be asked, instead of saying that mail or another service it watches is down. A rate limit, a fault at GitHub or a lost connection shows as `unproven` and wakes nobody. A failed run that was already reported stays red until a newer run passes.

A `github_run` entry in `fleet.json` can set `max_hours`: a newest run that is older (26 hours unless set) is red even if it passed. `doctor --probe` no longer advises reinstalling a branch build when GitHub didn't finish comparing it with main.
