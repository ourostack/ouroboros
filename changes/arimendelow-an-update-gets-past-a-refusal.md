An automatic `ouro-v2` update that found its quiet moment no longer loses it when GitHub refuses to list releases again: it installs the release it had already found.

When `ouro-v2` can't look for a release, the error and `auto-update.log` now say why `gh` failed (its exit status and first line, or that it took too long) as well as what GitHub answered. They suggest signing in or setting a token only when `gh` is missing or signed out.
