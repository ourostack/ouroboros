`ouro hatch --answers <file>` now takes everything `ouro-v2 hatch` asks: what the person wants help with (`helpWith`), how the agent talks (`manner`), the computer it lives on (`computer`), the model and a Telegram bot to talk to it on (`talk`). Before, `ouro` dropped those without a word. A file with any of them goes to ouro-v2 as it is, so there is one way to make an agent from a full set of answers. A file with only the four older answers works as before.

`--answers` and the other flags that read a secret from a file also read one saved by Windows PowerShell.
