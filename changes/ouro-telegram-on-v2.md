`ouro connect telegram` sets Telegram up for an agent that runs on ouro-v2 on a Mac. Give it the bot's token from @BotFather: it tests the token, keeps it in the keychain, starts listening and says when messages get in. Run it again to change the bot. `--api-key-file /dev/stdin` takes the token from another program.

A friend linked with `ouro friend link --provider telegram-user` is now known to an agent on ouro-v2 when they write on Telegram.

`ouro doctor` now says so when Telegram stops handing an ouro-v2 agent its messages, such as when another program uses the same bot.
