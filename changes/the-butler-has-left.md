The Media Server Butler's code is no longer in Ouroboros. He is his own product at [ourostack/butler](https://github.com/ourostack/butler), which runs on this package and releases his image and installer. `@ouro.bot/cli` no longer carries his Unraid files, his tools or his `sanctuary-*` programs, so it is smaller to install. A server that already runs him is not affected: his image pins the Ouroboros version it was built with.

A product that runs on Ouroboros now has a fixed list of modules it may import, `docs/extension-api.json`, and a build fails if one of them goes missing.
