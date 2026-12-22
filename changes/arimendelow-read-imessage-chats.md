Agents can read your iMessage and SMS chats on your Mac. Ask what someone said, or to catch up on a group, and the new `read_chat` tool finds the chat by its name or the people in it and reads it from the Mac's own Messages app. Every answer says when the newest message on that Mac arrived, so a copy that has stopped receiving is easy to spot. The tool only reads, and only in Family-trust turns. The agent's own shell can't reach the reader behind it, even with network access.

Set it up once with `ouro-v2 connect-messages`. It installs [imsg](https://imsg.sh) for launchd to start. macOS may ask you to allow `imsg` under Full Disk Access; that grant is tied to imsg's own signature, so Ouroboros updates don't break it.

`ouro-v2 doctor --probe` says when that reader is set up but macOS won't let it read.
