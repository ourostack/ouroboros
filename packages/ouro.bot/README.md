# `ouro.bot`

`ouro.bot` is the `npx`-friendly bootstrap wrapper for [`@ouro.bot/cli`](https://www.npmjs.com/package/@ouro.bot/cli) — the Ouroboros agent harness.

[ouroboros.bot](https://ouroboros.bot/) · [GitHub (`ourostack/ouroboros`)](https://github.com/ourostack/ouroboros) · [Rust v2 Engine Preview](https://github.com/ourostack/ouroboros/tree/main/engine)

## Quickstart

Requires **Node.js 22 or later** (macOS, Linux, or Windows WSL2):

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

## v1 (npm) and Rust v2 (`ouro-v2`)

- **Today (`npx ouro.bot@latest`)**: installs and runs the shipping TypeScript **v1** alpha runtime (`@ouro.bot/cli`).
- **Next (`ouro-v2`, preview)**: the clean-sheet 22-crate Rust v2 engine lives under [`engine/`](https://github.com/ourostack/ouroboros/tree/main/engine) with standalone cross-platform binaries (`v2-*` prereleases on GitHub Releases), native Apple SwiftUI and Windows WinUI 3 companions, and a lossless, reversible `.ouro` bundle cutover path documented in [`docs/migrations/v1-to-v2-cutover.md`](https://github.com/ourostack/ouroboros/blob/main/docs/migrations/v1-to-v2-cutover.md).

## Links

- Architecture RFC (v2 Rust Engine): [RFC 0001](https://github.com/ourostack/ouroboros/blob/main/docs/rfc/0001-ouroboros-v2-rust-engine.md)
- Documentation Index: [`docs/README.md`](https://github.com/ourostack/ouroboros/blob/main/docs/README.md)
- Cross-Machine Agent Setup: [`docs/cross-machine-setup.md`](https://github.com/ourostack/ouroboros/blob/main/docs/cross-machine-setup.md)
- Security Policy: [`SECURITY.md`](https://github.com/ourostack/ouroboros/blob/main/SECURITY.md)
- License: MIT
