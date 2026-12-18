The agent chooses when a chat message is an inline reply. On iMessage, Telegram and Teams, replies go out top-level unless the agent names a message to answer with the new `in_reply_to` argument of `send_message` or `send_choice_card`. Only the first part of a long message answers inline. The sense no longer guesses a reply target from the person's latest message.

The agent sees the ids it needs. A chat turn's `<turn_context>` now has the `message_id` of the message being answered. When the person wrote an inline reply, the `[replying to ...]` line also shows the id of the message they answered, so the agent can stay in that thread.

A Teams channel thread and a Telegram forum topic are where a message lives, so replies still go into them. Telegram now sends replies into the topic itself (`message_thread_id`). A plain Telegram reply no longer opens a separate thread: it stays in the chat and names the message it answers, as Teams chats already did.
