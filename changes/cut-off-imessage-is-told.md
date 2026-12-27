If a restart interrupts an iMessage, `peek_session` and the chat's next turn now warn when it may already have arrived. The agent holds back duplicates across a restart and while a send is in progress. Receipt checks leave time for a late refusal and stop after ten minutes without guessing whether the message arrived.

When the first part of a long iMessage is refused on a retry after a later part arrived, the agent is told the message went out in part instead of "nothing was sent".

When an iMessage turn is cut off, another turn writes in the same chat, and the first turn then finishes, the friends server is now told what the first turn said. It used to be told the other turn's message again instead.
