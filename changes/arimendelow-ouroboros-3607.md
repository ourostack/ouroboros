A message one of an `ouro-v2` agent's sessions writes for a chat that is busy no longer goes out as written after the people there have moved on. If someone wrote in the chat while it waited, it goes back unsent to the session that wrote it, which sends it, changes it or drops it. With nobody writing, it goes out once, as before.

The turn running in a chat can end a message another session gave it to say, with the new tool `drop_message`, and the session that wrote it is told.

A session judging a returned message leaves the original job's watched-command news for its retry, including when that judgement resumes after an approval.
