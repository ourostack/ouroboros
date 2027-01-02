When an agent sets up a new agent on somebody's GitHub Copilot account, it can now sign that person out of `gh` on a shared computer without cutting the new agent off. Since `gh` 2.106.0 a plain `gh auth logout` cancels the token, so the new agent would have stopped answering; the `set-up-an-agent` skill now says to use `--no-revoke`.

Somebody who says the Telegram they are writing from isn't theirs no longer has their new agent held back or switched off over it. The account that wrote to the new bot decides.
