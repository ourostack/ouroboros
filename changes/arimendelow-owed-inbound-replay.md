A message whose turn failed is no longer lost once the cause is fixed. It stays owed until something answers it, and the agent answers it without anyone writing again:

- When the daemon starts on a new build, each chat with owed messages gets one turn on its newest one, with the earlier ones as context, so the person gets a natural answer within moments of the fix being installed. That turn also sees what the agent has sent the chat since, so an answer already given some other way isn't repeated. A restart on the same build doesn't try again, a pause holds it until resume, and when the newest owed message is more than a day old the agent decides whether a reply still makes sense.
- Any later turn in that chat is shown the owed messages first, so its answer covers them.
- The recovery turn after a failure now answers by default, in a group too, and quotes the chat's other owed messages. It stays quiet only when the moment has truly passed.
- The owner's turns now say when a chat has owed an answer for more than 10 minutes: which chat, how many messages and since when.
