When the AI model's provider blocks a turn, the agent now knows. Before, the whole turn vanished from what it saw next: the message, what it had already answered and what it had already done. Now a note stands in its place with whose message it was, when, that the provider blocked it, what was already sent, and which tools ran. The blocked words themselves stay out, because they could get the next turn blocked too. That goes for replies to a blocked message and for messages still waiting for an answer.

The person always hears that the agent stopped, also when part of an answer had already gone out. In a group, that notice goes out only if the message was for the agent or it had already started answering.

A note from another of the agent's sessions is no longer lost with a blocked turn. The next turn is told which notes there were, `peek_session` opens one at a time with `message`, and the session that sent it sees `steer_blocked` instead of `steer_delivered`.

The same kind of note now stands wherever a message was taken out of what the model is sent, such as one the agent removed itself.
