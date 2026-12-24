`ouro connect` works for an agent that runs on ouro-v2. It tests each lane's model and says what the agent searches the web with and how each channel (iMessage, Teams, mail, Telegram, voice, A2A) is doing, with the command to run next. It no longer asks for a vault or a BlueBubbles setup that ouro-v2 doesn't use.

New: `ouro connect search` gives an agent on ouro-v2 a Tavily or Brave Search key. The key is tested with one search before it is saved, and used from the next search with no restart. `--api-key-file /dev/stdin` takes it from another program.
