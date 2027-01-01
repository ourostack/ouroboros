# `ouro.bot`

`ouro.bot` is the `npx`-friendly bootstrap wrapper for [`@ouro.bot/cli`](https://www.npmjs.com/package/@ouro.bot/cli) — the Ouroboros agent harness.

[ouroboros.bot](https://ouroboros.bot/) · [GitHub (`ourostack/ouroboros`)](https://github.com/ourostack/ouroboros) · [Ouroboros v2](https://github.com/ourostack/ouroboros#two-engines-one-bundle-format)

## New here?

Run `npx ouro.bot@latest` to make your first agent ([what you need first](https://github.com/ourostack/ouroboros#install-v2)). Ouroboros has two engines. On a Mac or a recent Linux with no agents yet (WSL2 too), it installs v2 and makes yours on that. v1 takes survival fixes only.

[What state each engine is in, and which to pick](https://github.com/ourostack/ouroboros#two-engines-one-bundle-format) · [Moving an agent from v1 to v2, and back](https://github.com/ourostack/ouroboros/blob/main/docs/migrations/v1-to-v2-cutover.md)

## Quickstart for v1

Requires **Node.js 22.12 or later** (macOS, Linux, or Windows WSL2):

```sh
npx ouro.bot@latest up      # install @ouro.bot/cli, set up the ouro command, and start the daemon
source ~/.zshrc             # or open a new terminal so ~/.ouro-cli/bin is on PATH
ouro status
```

Running `npx ouro.bot@latest` performs a clean, versioned install under `~/.ouro-cli/`:

- Installs `@ouro.bot/cli` at the exact version matching `ouro.bot` into `~/.ouro-cli/versions/<version>/`, or an earlier one while npm isn't serving that version yet
- Links `~/.ouro-cli/CurrentVersion` and installs a recovery launcher (`~/.ouro-cli/bin/ouro`)
- Adds `~/.ouro-cli/bin` to your shell profile (`zsh`, `bash`, or `fish`)
- Passes any CLI arguments straight through to `ouro`

After first install, use `ouro` directly:

```sh
ouro                        # open the interactive home deck
ouro hatch                  # create a new agent bundle and vault
ouro chat <agent>           # chat with your agent in the terminal
ouro status                 # inspect daemon health, agents, senses, and workers
ouro version                # show the installed ouro and ouro-v2
ouro rollback               # go back after an update broke something
```

## Links

- Architecture RFC (v2 Rust Engine): [RFC 0001](https://github.com/ourostack/ouroboros/blob/main/docs/rfc/0001-ouroboros-v2-rust-engine.md)
- Documentation Index: [`docs/README.md`](https://github.com/ourostack/ouroboros/blob/main/docs/README.md)
- Cross-Machine Agent Setup: [`docs/cross-machine-setup.md`](https://github.com/ourostack/ouroboros/blob/main/docs/cross-machine-setup.md)
- Security Policy: [`SECURITY.md`](https://github.com/ourostack/ouroboros/blob/main/SECURITY.md)
- License: MIT
